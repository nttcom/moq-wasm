# [S] Start a local forwarded PUBLISH after the Largest Object as of the PUBLISH's arrival

Next: test a namespace subscriber whose forwarded PUBLISH leaves after the publisher's first group; `send_to` reads `largest_known` then (`services/relay/src/modules/control_plane/sequences/downstream_publish.rs:109`).

## Goal

A viewer already subscribed to the namespace gets the track from its first group. The offer is spawned before PUBLISH_OK but waits for the namespace announcement, so it can start after groups sent meanwhile; found by reading.
`PublishOffer::RemoteRelay` already carries the Largest Object as of arrival (`sequences/publish.rs`).
