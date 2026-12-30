# [L] Let only the egress scheduler decide what of a subscription's range is sent

Next: extend `docs/architecture/relay/models/egress_scheduler.qnt` with a send task that stops for a range reason and hands its position back, before changing code.

## Goal

A range change (End Group, Start Location, Forward) is judged in one place, so no object in range is lost between the two judges of today: `ScheduledRuns::record` takes a run once (`services/relay/src/modules/data_plane/egress/scheduler.rs:104`), and each send task judges the range again (`interruption`, `group_sender.rs:206`).
Of the 48 `fix(relay)` commits from 2026-12-15 to 2026-12-30, 21 touch egress or `DeliveryControl` (counted by file, not by cause). `high/relay-end-group-update-races-new-group.md` and `medium/relay-update-loses-groups-already-scheduled.md` are two losses of this split.

## Plan

Decided 2026-12-30: the scheduler keeps a position per run; a task that stops for a range reason returns its position, and the run can be scheduled again. No wire change.
Do it before draft-23's range filters and fills reach the relay, which add more ways to change a range.
