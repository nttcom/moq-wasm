# [S] Refuse a relay publisher on a track only relay subscribers wait for

Next: in `Track::takes` (`services/relay/src/modules/directory/track.rs:495`), take a relay publisher only while `wants` holds, on the first creation too.

## Goal

A relay subscriber is not answered SUBSCRIBE_OK from a relay publisher without a client on the track (split horizon).
Today it is, then told PUBLISH_DONE as its reservation goes: a client SUBSCRIBE starts the creation, a relay SUBSCRIBE waits for it, the client cancels, and the relay publisher's SUBSCRIBE_OK still joins the track (`is_first_creation`). The publisher can be the subscribing relay itself.
Found 2026-12-17 by `docs/architecture/relay/models/track.qnt`; the model-based test replays the trace on the relay.

## Plan

Change `takes` in the model with the code, and let `splitHorizon` cover an accepting relay subscriber again (drop `phase == Subscribed`).
`a_relay_subscriber_left_alone_does_not_keep_a_relay_publishers_upstream_alive` (`control_plane/tests/message_sequences.rs`) expects today's SUBSCRIBE_OK and PUBLISH_DONE; with the change the relay subscriber gets SUBSCRIBE_ERROR.
