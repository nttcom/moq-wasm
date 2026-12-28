# [S] Repeat the start the publisher uses in the first update of a PUBLISHed track

Next: `repeated_update` (`crates/moqt/src/modules/moqt/domains/subscriber/update.rs:345`) resolves a relative filter against the Largest Object of the PUBLISH, not of the moment PUBLISH_OK reached the publisher.

## Goal

An update that only changes the priority or Forward State does not move the start back. With NextGroupStart, a group written before PUBLISH_OK arrived is joined after its first object once such an update arrives, when the publisher is an `OriginalPublisher` without a relay between.
