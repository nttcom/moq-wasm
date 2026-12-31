# [S] End relay consumers once only relay publishers can feed the track

Next: make `Track::serves_relay_consumers` (`services/relay/src/modules/directory/track.rs`) count fresh attempts to client publishers and lookups only, and update `track.qnt` with it.

## Goal

A track loses its client producer, and the lookup finds only another relay that has not answered yet, or another relay already feeds the track. Its relay consumers end at once, and `docs/architecture/relay/architecture.md` ("Split horizon") says so.
Today the unanswered SUBSCRIBE to that relay keeps them until it is answered, refused or overdue (2 s), so the downstream relay looks for the publisher later.

## Plan

Tests first: a slow relay found by the lookup after a loss, and a client producer leaving a track that a relay also feeds. Then use `has_fresh_attempt_for(SessionPeer::Relay)`.
