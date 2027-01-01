# [M] Count live request IDs per namespace in the namespace watchers

Next: keep the live request IDs of a namespace at `crates/moqt/src/modules/moqt/domains/namespace_watchers.rs:72`; `crates/moqt/src/modules/client/track_watch.rs:168` also keys by namespace only.

## Goal

A namespace withdrawn and published again at once can end withdrawn: the old PUBLISH_NAMESPACE reset is on its own stream and can arrive after the new announcement.
Measured: request only, 17-19 of 150-300 rounds; request and NAMESPACE, 15-30 of 150. Test: publish both ways, republish at once, `watch_namespaces` ends active.
After a session moved, an announcement of a previous server that the new server repeats gets no end of its own, so a count of live request IDs must drop the older one.
