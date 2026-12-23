# [S] Test the order in which the relay replays held requests

Next: extend the tests around `held_forwarded_publish` (`services/relay/src/modules/control_plane/session_workers/session_worker.rs:847`) with two held requests for one subscription.

## Goal

A test fails when `SUBSCRIBE_UPDATE` and `UNSUBSCRIBE` held during a forwarded PUBLISH run in another order than they arrived. Today all 1034 relay tests pass with the replay loop (`session_worker.rs:278`) reversed, which would leave a viewer with an outdated update.
