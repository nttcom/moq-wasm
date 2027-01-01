# [S] End the namespace subscription of a dropped `TrackFollower`

Next: call `Routes::unsubscribe_dropped` in `impl Drop for TrackFollower`, `crates/moqt/src/modules/client/track_follower.rs:88`, only once its SUBSCRIBE_NAMESPACE was accepted: `follow_track` builds the follower before subscribing, and a refused one must not withdraw another watch's prefix.

## Goal

Dropping a `TrackFollower` sends UNSUBSCRIBE_NAMESPACE as a dropped `NamespaceWatch` or `TrackWatch` does. Today the peer keeps announcing the namespace, and a new `follow_track` of it fails with NAMESPACE_PREFIX_OVERLAP. Found by reading.
