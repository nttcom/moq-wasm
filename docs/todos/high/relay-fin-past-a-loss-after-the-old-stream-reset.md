# [M] Send no FIN past objects lost before a resumed stream

Next: in `services/relay/src/modules/data_plane/tests/upstream_runs.rs`, reset the old stream before the next one opens, after a viewer paused and resumed; `start_run_if_reopening_aborted` (`services/relay/src/modules/data_plane/cache/track_cache/ledger.rs:470`) starts a new run.

## Goal

A FIN covers no lost object. Today a viewer with 0 and 1 resumes, the old stream's reset is read, a stream starts at 4 and ends with a FIN, and the viewer gets 4 and a FIN although 2 and 3 never came (probed 2027-01-01).

## Plan

Open: whether the viewer's stream may take the FIN of a new run that does not start at the next object the viewer lacks.
