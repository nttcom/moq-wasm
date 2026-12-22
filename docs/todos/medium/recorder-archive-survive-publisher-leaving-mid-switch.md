# [S] Keep a MoQ recording when a publisher leaves during a track switch

Next: decide how `record_part` (`services/recorder/src/archive.rs:179`) treats a video or audio SUBSCRIBE rejected with `TRACK_DOES_NOT_EXIST`; `subscribe_event_timelines` already skips it.

## Goal

A room recording finishes and stays replayable when a publisher changes its catalog and leaves at once. Today the rejected SUBSCRIBE fails the whole recording: a console E2E run logged `archive recording failed: ... peer rejected request 12 with TrackDoesNotExist`.

## Plan

`docs/architecture/recorder/architecture.md` ("Integrity") says any subscription error fails a MoQ recording, so change that rule in the same PR.
