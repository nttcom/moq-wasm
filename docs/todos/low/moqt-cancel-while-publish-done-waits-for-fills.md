# [S] Tell the application when a peer cancels a subscription whose PUBLISH_DONE waits for its fills

Next: in `finish_incoming` (`crates/moqt/src/modules/moqt/version/draft18/request_streams/incoming.rs:946`), raise `Unsubscribe` while PUBLISH_DONE is not written yet.

## Goal

The relay cancels the upstream FETCH of a draft-23 fill as soon as nobody wants it. Today `moqt` resets the fill's stream and tells nobody, so that FETCH lasts until the fill time limit (20 s by default) or the end of the session.
Found by reading.
