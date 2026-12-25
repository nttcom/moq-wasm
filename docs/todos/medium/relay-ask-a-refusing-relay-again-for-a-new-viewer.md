# [S] Ask a relay that refused again when the publisher moves to it during a first SUBSCRIBE

Next: in `silent_publisher_tests.rs`, let relay B refuse at once and relay A later, with the publisher on relay B by then; the viewer is refused.

## Goal

A viewer's first SUBSCRIBE asks relays A and B while the publisher moves from A to B, and is served by B.
Today it gets `TRACK_DOES_NOT_EXIST` once A refuses too: a search on a track that never lost a publisher asks each one once (`PublisherSearch::ask_again` in `services/relay/src/modules/directory/publisher_search.rs`).
It needs B to refuse before the publisher arrives, as with another publisher there that does not have the track, and A to refuse before B announces the new one.

## Plan

Open: `MAX_LOOKUPS` for these searches too would ask every publisher three times for a track that does not exist.
