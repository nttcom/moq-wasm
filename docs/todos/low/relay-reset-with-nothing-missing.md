# [M] End a subgroup with a FIN when the viewer has every object

Next: turn the violations of `egress_subgroup_runs_without_fix_sparse` and `_without_fix_superseded` (`docs/architecture/relay/models/egress_subgroup_runs.qnt`) into tests with `RelayHarness`.

## Goal

A viewer that got every object gets a FIN (draft-14 §10.4.3), not a reset; no object is lost. Reproduced (2026-12-31) in two cases.
- The IDs have a gap that one stream skipped, a stream that joined midway ended with a FIN, and the first one was reset.
- A slow viewer is still being sent a finished run when a third stream reopens the subgroup.

## Tried

Counting the IDs an object's `follows` skips into `given_until`, and keeping a superseded run's FIN (2027-01-01): with objects 0, 1, 2, 6 the viewer got a FIN without object 1, where only the lagging `given_until` resets today.
Fix `high/relay-fin-past-an-object-of-an-earlier-run.md` first.
