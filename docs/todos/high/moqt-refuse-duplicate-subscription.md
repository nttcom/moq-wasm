# [L] Refuse a second subscription to a track with DUPLICATE_SUBSCRIPTION

Next: make `services/relay` keep a viewer's SUBSCRIBE when the publisher refuses the relay's own SUBSCRIBE as a duplicate and that publisher's PUBLISH feeds the track or is arriving; today the code goes to the viewer (`services/relay/src/modules/control_plane/sequences/subscribe.rs:312`).

## Goal

`OriginalPublisher::accept_subscribe` (`crates/moqt/src/modules/moqt/domains/original_publisher.rs:802`) refuses a SUBSCRIBE for a track the peer already takes on that connection; today it adds a second outlet and sends every object twice.
draft-18 §5.1: at most one subscription per Track and role; a request for a second MUST fail with DUPLICATE_SUBSCRIPTION, also while a PUBLISH awaits PUBLISH_OK.

## Plan

`docs/architecture/moqt/state-machines.md:102` leaves the two outlets to the relay's UNSUBSCRIBE and does not weigh the draft-18 rule; revise it and `origin_sessions.qnt` with the change.
Fix first: the recorder subscribes `catalog` again without UNSUBSCRIBE (`services/recorder/src/archive.rs:183`), and `sdk/js/js/src/media/callStates.ts` retries every code but TIMEOUT each 500 ms.
Keep accepting a SUBSCRIBE after the UNSUBSCRIBE of a PUBLISH and one on the new connection of a migrating session; a draft-14 peer gets INTERNAL_ERROR.
