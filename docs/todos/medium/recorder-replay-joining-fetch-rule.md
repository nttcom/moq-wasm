# [S] Judge replay's Joining FETCH with the shared rule

Next: call `FetchHandler::check_joining` in `fetch_target`, `services/recorder/src/replay.rs:283`, before `resolve_joining_fetch`.

## Goal

A replay session refuses the same Joining FETCHes as the relay: on draft-14 one that joins a subscription without the Largest Object filter (§9.16.2), on draft-18 one that joins a subscription with Forward State 0 (§10.12.2). Replay answers both with objects.
