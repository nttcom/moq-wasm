# [L] Do not hold viewers and later requests behind a publication that ends during a dial

Next: let `UpstreamPublishDone::handle` end the publication off the session worker (`services/relay/src/modules/control_plane/sequences/upstream_publish_done.rs`), keeping it ahead of the session's cleanup and of a PUBLISH of the same track.

## Goal

A publisher of short tracks, and its local viewers, are not slowed by a remote relay that is unreachable or silent. Today PUBLISH_DONE or a disconnect waits for the offers, up to 6 s (3 s dial, 3 s answer): local viewers learn of the end late, and the session's later requests wait.
