# [M] Send a moving PUBLISH's unreported objects to the new server

Next: in `set_targets` (`crates/moqt/src/modules/moqt/domains/original_publisher.rs`), queue the objects written since the PUBLISH from the track's cache on the new outlet, and keep `skip_unreported_objects` for what the cache no longer holds.

## Goal

An object written between the PUBLISH to the new server and its PUBLISH_OK is not lost there, and the rest of its group follows at once instead of from the next group.
A subgroup track that stays in one group, as the browser SDK's event timelines and chat do, otherwise sends the new server nothing more once this happens.
