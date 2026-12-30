# [S] Forget a departed publisher's Largest Object when another only publishes the namespace

Next: test a publisher leaving while another client still publishes the namespace; `has_track_publisher` then skips `publisher_left` (`services/relay/src/modules/control_plane/sequences.rs:187`).

## Goal

A publisher that takes over and starts at lower Locations is believed. Today the old Largest Object stays, so a new viewer is told it and can get nothing until the new publisher passes it.
Since the relay keeps reported Largest Objects (#3091); found by reading.
Probably seen once (cause not confirmed): `moq-cli` published `anon/live`, the iOS example published the same namespace and left, and new viewers got `the catalog lists no track to play` until `moq-cli` restarted.
