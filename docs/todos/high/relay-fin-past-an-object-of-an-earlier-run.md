# [M] Send no FIN while the viewer lacks an object of an earlier run

Next: turn the sequence below into a test in `services/relay/src/modules/data_plane/egress/group_sender.rs`; the new run starts past the cached objects (`start_run_if_reopening_aborted`, `services/relay/src/modules/data_plane/cache/track_cache/ledger.rs:481`).

## Goal

A FIN covers no object the viewer lacks (draft-18 §11.4.3). The viewer gets 0 and 2, then the streams that brought them are reset. A stream from 2 brings 3 and ends with a FIN; before that FIN another brings 0 and 1, and it is reset after.
The viewer gets 3 and a FIN, never object 1, which the relay holds (reproduced 2027-01-01).
