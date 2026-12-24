# [S] Report one PublishDone for a PUBLISH_DONE that arrives before the PUBLISH_OK is sent

Next: skip recording an already-ended PUBLISH at `crates/moqt/src/modules/moqt/control_plane/handler/publish_handler.rs:129`, with a draft-14 test that fails first.

## Goal

A session following GOAWAY raises one `PublishDone` per subscription. `ok` records the PUBLISH as served even after its `PUBLISH_DONE` was handled, so the end of the connection reports a second one with `GOING_AWAY`.
Found by reading.
