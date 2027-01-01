# [M] Deliver small objects when the relay is short of CPU

Next: profile the relay under `audio-fanout` of `tests/relay-bench` with a busy loop on every CPU, starting at `services/relay/src/modules/data_plane/egress/group_sender.rs`.

## Goal

With the CPUs overloaded, a subscriber of 50 small groups per second gets all of them late, as moq-dev's relay manages, instead of losing 5% to 43% of them (`docs/performance/relay/README.md`, "Where moq-wasm is worse").

## Plan

Under overload the relay spends 35 µs of CPU per object, moq-dev 25 µs, and holds 1.6 GiB against 0.4 GiB. At normal load moq-dev needs more per object than this relay, so it probably sends more per packet when it is behind. Nobody has checked that.
Open: which objects are lost, and whether the relay resets their streams or never opens them.
