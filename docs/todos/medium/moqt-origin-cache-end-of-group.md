# [M] Cache the End of Group status object in the OriginalPublisher origin cache

Next: in `crates/moqt/src/modules/moqt/domains/original_publisher.rs:725`, store the End of Group at `(group_id, largest.object_id + 1)` in `OriginTrack::cache` and close the numbering's group range there.

## Goal

Late joiners and FETCH learn that a group ended: draft-14 §10.2.1.1 and draft-18 §11.2.1.1 say the End of Group status object SHOULD be cached. Today `end_group` closes `ObjectNumbering` but caches no End of Group, so FETCH serves only the normal objects and a joining subscription waits for the next group.

## Open questions

- A draft-18 FETCH carries no Object Status (§11.2.1.1). If the End of Group becomes the origin's Largest Location, a relay that fetches from the origin expects an object there, never receives it, and refuses the joining FETCH of a `write_group` track with "No publisher has the whole range" (five `relay` tests fail).
- Either the relay first treats the tail a draft-18 FETCH_OK covers as non-existent, or the origin caches the End of Group without moving its Largest Location, and then only a standalone FETCH on draft-14 sees it.
