# [M] Find why the relay and `track.qnt` disagree when a relay's SUBSCRIBE registers

Next: in Lima, run `SEED=14044 docs/architecture/moqt/models/mbt.sh ../../relay/models/track.qnt` (default 500 traces); it fails in `check` (`services/relay/src/modules/directory/track/model_based_tests.rs:755`).

## Goal

The replay passes with that seed, with the wrong side fixed: the relay or the model.
Seen on `1b04743c0`: at step 72 of `trace_26`, `register x="r1"` leaves a new entry (`generation: 2`, `Creating`, one relay reservation) in the model and no entry in the relay.
CI's `model-based-tests` picks a random seed, so it fails now and then on unrelated PRs.

## Plan

Compare `upstreamGone` in `docs/architecture/relay/models/track.qnt` with `accept` in `services/relay/src/modules/control_plane/sequences/subscribe.rs`. The cause is not known yet.
