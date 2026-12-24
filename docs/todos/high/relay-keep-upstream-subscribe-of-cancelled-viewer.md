# [M] Serve a viewer that arrives after the only viewer cancelled a slow SUBSCRIBE

Next: turn the sequence below into a draft-18 test with real sessions (`connect_draft18_client`), then look at how `release_reservation` drops a track whose upstream SUBSCRIBE is unanswered.

## Goal

The publisher answers after 3 s. Viewer 1 leaves after 1 s and viewer 2 subscribes: viewer 2 is served at 3 s.
Today it gets `TIMEOUT` after 10 s: its new track entry sends a second SUBSCRIBE on the same session, the late SUBSCRIBE_OK belongs to the old entry, and the relay waits `PUBLISH_HANDOFF_TIMEOUT` for a PUBLISH that never comes (`gives_way_to_publish` in `pending_producer_task.rs`).

## Plan

Open: keep the entry until the upstream SUBSCRIBE is answered, or cancel that SUBSCRIBE when the last viewer leaves so that the second one is no duplicate.
