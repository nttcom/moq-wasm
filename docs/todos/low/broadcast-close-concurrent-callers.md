# [S] Make a second concurrent `Broadcast::close` wait for the first

Next: keep the close result in `Lifecycle` (`crates/broadcast/src/broadcast.rs`) and have later calls await it.

## Goal

A caller of `close` that runs while another close is in flight resolves after PUBLISH_NAMESPACE_DONE and sees the first call's failure; today it resolves `Ok` at once.
Also `Lifecycle.sources` only grows: replace an entry when a source with the same `video` name is added again.
