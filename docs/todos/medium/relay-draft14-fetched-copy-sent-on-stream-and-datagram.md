# [S] Do not schedule a draft-14 fetched copy of a datagram as a stream

Next: in `Ledger::subgroup_runs_in_group` (`services/relay/src/modules/data_plane/cache/track_cache/ledger.rs:450`), decide which runs a copy with `forwarding_inferred` belongs to.

## Goal

When a draft-14 FETCH caches a datagram past the Largest Object a new subscription read, the subscription gets it on a stream, then again as a datagram when the live copy arrives (reproduced in review).
