# [M] Never send a client to a relay that is stopping too

Next: in `services/relay/src/relay_server/drain.rs`, add a test where two relays stop at once and the first reads `find_migration_candidates` before the second is marked `draining`.

## Goal

When the relays of a group stop together, every GOAWAY names a relay that keeps running.
Measured on GKE with two relays stopped 48 ms apart: the first sent 4 of its 11 sessions to the second. They never moved, and the 3 tracks they published stopped for at least 35 s.

## Plan

`drain_client_sessions` marks this relay and reads the candidates at once, so a relay stopped slightly later still counts as `active`.
Open question: wait briefly before reading the candidates, or let a stopping relay accept a client and send it on.
