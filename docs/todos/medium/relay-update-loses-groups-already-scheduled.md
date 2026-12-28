# [M] Schedule a subgroup again when a widened End Group makes its objects wanted again

Next: add a test that narrows End Group while a send task waits on an open subgroup, then widens it (draft-18); `ScheduledRuns::record` never takes a run twice (`services/relay/src/modules/data_plane/egress/scheduler.rs`).

## Goal

An update that brings objects back into range gets them delivered. Today the send task ends as past End Group (`SubgroupNext::PastEnd` in `group_sender.rs`) and the run is not scheduled again, so the rest of the group is lost while the subscription stays open.
draft-14 cannot widen (§9.10).

## Plan

Keep the task waiting, or let the scheduler take the run again once the range covers it.
