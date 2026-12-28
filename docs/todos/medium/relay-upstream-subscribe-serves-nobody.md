# [S] Release an upstream SUBSCRIBE that ends up serving nobody

Next: add the seed below to `services/relay/proptest-regressions/modules/directory/tests/operation_sequences.txt`, run `cargo test -p relay --lib operation_sequences`, and look at `Track::takes` (`services/relay/src/modules/directory/track.rs:487`).

## Goal

The relay keeps no SUBSCRIBE at a publisher once no subscriber or reservation is left. A session publishes a track and subscribes to it, another session announces the namespace and accepts the relay's SUBSCRIBE, then the first session's subscription ends: the SUBSCRIBE stays (`the upstream SUBSCRIBE to session 1 for room-member--video serves nobody`).
Found by a random case on 2026-12-25; it fails on `master` at `57fd77079`.

## Plan

`cc c9730fcdc48e1d4909b688620c647a263f2358782abdedf165df02ee4843b1d4`. Open question: whether the running relay reaches this order, or only the test's harness does.
