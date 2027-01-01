# [S] Deliver PUBLISH_DONE written just before the previous connection retires

Next: make `retire` (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs`) wait until what `publish_done_on` (`crates/moqt/src/modules/moqt/domains/publisher.rs`) wrote is delivered before it closes the connection.

## Goal

The previous server gets PUBLISH_DONE and every object when `end_track` runs near the end of a move. Once written, the request no longer holds the connection, and the close discards what was not delivered yet.
A race test on a multi-threaded runtime lost PUBLISH_DONE, sometimes with the last objects, in about 1 round of 7, and a draft-18 test that ends the track right after the move lost it in every round; neither did with a 200 ms wait before the close.
