# [S] End the namespace subscription of a dropped `TrackWatch`

Next: decide in `impl Drop for TrackWatch`, `crates/moqt/src/modules/client/track_watch.rs`, whether to send UNSUBSCRIBE_NAMESPACE as `close` does or to document that `close` is required.

## Goal

Dropping a `TrackWatch` without `close` only removes its handler, so the relay keeps announcing the prefix to a session that ignores it. Found by reading; not reproduced.
