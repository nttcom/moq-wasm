# [S] Stop a released VideoPublisher from taking the next keyframe request

Next: give `MediaSource::keyframe_request` (`sdk/mobile/src/media_broadcast.rs`) a way to end while pending, as `close()` does for the pulled streams.

## Goal

A second Swift `VideoPublisher` on one `MediaSource` gets every request. The released one still has a pending call, and `notify_one` can wake it instead (read from the code, not reproduced).
